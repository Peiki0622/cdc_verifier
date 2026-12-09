module v_single_packed_shift (
    input  logic clk_a,
    input  logic clk_b,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;
    end

    logic [1:0] sync_sr;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) sync_sr <= 2'b00;
        else        sync_sr <= {sync_sr[0], src_q};
    end
    assign q_out = sync_sr[1];
endmodule
