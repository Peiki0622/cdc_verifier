module v_bus_gray_xor_swapped (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       inc_a,
    output logic [4:0] gray_out
);
    logic [4:0] bin_q;
    (* cdc_gray *) logic [4:0] gray_q;
    wire  [4:0] bin_n  = bin_q + {4'd0, inc_a};
    wire  [4:0] gray_n = (bin_n >> 1) ^ bin_n;

    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            bin_q  <= 5'd0;
            gray_q <= 5'd0;
        end else begin
            bin_q  <= bin_n;
            gray_q <= gray_n;
        end
    end

    logic [4:0] sync1, sync2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin sync1 <= 5'd0; sync2 <= 5'd0; end
        else        begin sync1 <= gray_q; sync2 <= sync1; end
    end
    assign gray_out = sync2;
endmodule
