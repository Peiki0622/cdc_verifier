module b_mem_write_addr_foreign (
    input  logic       wclk,
    input  logic       rclk,
    input  logic       rst_n,
    input  logic       we,
    input  logic [7:0] wdata,
    input  logic [3:0] raddr,
    output logic [7:0] rdata
);
    logic [7:0] mem [0:15];
    logic [3:0] foreign_waddr;
    always_ff @(posedge rclk or negedge rst_n) begin
        if (!rst_n) foreign_waddr <= 4'd0;
        else        foreign_waddr <= foreign_waddr + 4'd1;
    end

    always_ff @(posedge wclk) begin
        if (we) mem[foreign_waddr] <= wdata;
        rdata <= mem[raddr];
    end
endmodule
