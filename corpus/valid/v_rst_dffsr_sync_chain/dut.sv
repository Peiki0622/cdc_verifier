module v_rst_dffsr_sync_chain (
    input  logic clk,
    (* reset_polarity = "low" *) input logic arst_n,
    input  logic set_n,
    input  logic d_in,
    output logic q_out
);
    logic s1, s2;
    always_ff @(posedge clk or negedge arst_n or negedge set_n) begin
        if (!arst_n)     begin s1 <= 1'b0; s2 <= 1'b0; end
        else if (!set_n) begin s1 <= 1'b1; s2 <= 1'b1; end
        else             begin s1 <= 1'b1; s2 <= s1;   end
    end

    always_ff @(posedge clk or negedge s2) begin
        if (!s2) q_out <= 1'b0;
        else     q_out <= d_in;
    end
endmodule
